use std::rc::Rc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc, Weekday};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, Subscription, Window,
    anchored, deferred, div, point, prelude::*, px,
};
use noon::utils::dates::{format_duration_en, format_iso_date, parse_iso_date};
use noon::{
    Button, ButtonSize, ControlHeight, DatePickerPanel, Dot, FontWeight, Icon, IconButton,
    IconName, MenuItem, ModalSurface, NoonAppExt, PopoverSurface, ProjectHue, Radius, Switch,
    TypeScale, shift_year_month, tabular_nums,
};
use pim_core::ical::{Tz, extract_conference_url, local_date_time_to_utc};
use pim_core::model::{
    Account, Calendar, CalendarId, ContactFrecency, EmailAddress, RecurrenceScope, RsvpStatus,
};
use pim_core::recurrence::guests_of;

use crate::actions::{
    CTX_EVENT_EDITOR, CTX_POPOVER, ConfirmItem, InputBackTab, InputTab, SelectNextItem,
    SelectPrevItem,
};
use crate::bridge::{CalendarEventCardVm, CalendarEventUpsertRequest};
use crate::calendar_layout::format_event_span;
use crate::calendar_menu::invited_status;
use crate::calendar_recurrence::{RepeatPreset, repeat_label, summarize_rrule};
use crate::multiline_input::{MultilineInputEvent, MultilineTextInput};
use crate::recipient_field::{RecipientField, RecipientFieldEvent, is_deliverable};
use crate::text_input::{TextInput, TextInputEvent};

const LABEL_WIDTH: f32 = 72.0;
const LABEL_GAP: f32 = 12.0;
const RECIPIENT_LABEL_WIDTH: f32 = 56.0;
const EDITOR_CHROME_HEIGHT: f32 = 230.0;
const MIN_BODY_HEIGHT: f32 = 240.0;
const TIME_CHOICE_MINUTES: i64 = 15;
const TIME_CHOICES: i64 = 24 * 60 / TIME_CHOICE_MINUTES;
const TIME_CHOICE_HEIGHT: f32 = 30.0;

pub enum EventEditorTarget {
    Create {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    },
    Edit(Box<CalendarEventCardVm>),
}

pub enum EventEditorEvent {
    Dismissed,
    Save(Box<CalendarEventUpsertRequest>),
    Delete,
    Respond(RsvpStatus),
}

/// What the editor needs to know about the workspace.
pub struct EventEditorContext {
    pub tz: Tz,
    pub accounts: Vec<Account>,
    pub calendars: Vec<Calendar>,
    pub contacts: Rc<[ContactFrecency]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorPopover {
    StartDate,
    EndDate,
    StartTime,
    EndTime,
    Repeat,
}

struct OpenPopover {
    kind: EditorPopover,
    /// Year and month a date picker shows.
    month: (i32, u32),
    highlighted: usize,
    scroll: ScrollHandle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorField {
    Title,
    Start,
    End,
    Repeat,
    Guests,
    Calendar,
}

type Problem = (EditorField, &'static str);

pub struct EventEditor {
    details_focus: FocusHandle,
    context: EventEditorContext,
    existing: Option<CalendarEventCardVm>,
    calendar_id: Option<CalendarId>,
    all_day: bool,
    rrule: Option<String>,
    title: Entity<TextInput>,
    start_date: Entity<TextInput>,
    start_time: Entity<TextInput>,
    end_date: Entity<TextInput>,
    end_time: Entity<TextInput>,
    location: Entity<TextInput>,
    guests: Entity<RecipientField>,
    notes: Entity<MultilineTextInput>,
    /// The start the end was last lined up with. Moving the start moves the end along.
    last_start: Option<NaiveDateTime>,
    popover: Option<OpenPopover>,
    /// The press that closed a popover. Its click may still land on the popover's own button.
    closed_by_press: Option<(EditorPopover, Point<Pixels>)>,
    has_tried_to_save: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EventEditorEvent> for EventEditor {}

impl EventEditor {
    pub fn new(
        context: EventEditorContext,
        target: EventEditorTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tz = context.tz;
        let (existing, start, end) = match target {
            EventEditorTarget::Create { start, end } => (None, start, end),
            EventEditorTarget::Edit(card) => {
                let (start, end) = (card.start_utc, card.end_utc);
                (Some(*card), start, end)
            }
        };
        let all_day = existing.as_ref().is_some_and(|card| card.is_all_day);
        let local_start = start.with_timezone(&tz).naive_local();
        let local_end = end.with_timezone(&tz).naive_local();
        let last_day = if all_day {
            local_end.date() - Duration::days(1)
        } else {
            local_end.date()
        };
        let (start_clock, end_clock) = if all_day {
            ("09:00".to_string(), "10:00".to_string())
        } else {
            (
                local_start.format("%H:%M").to_string(),
                local_end.format("%H:%M").to_string(),
            )
        };

        let mut input = |placeholder: &str, text: String, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, window, cx);
                input.set_text(text, window, cx);
                input
            })
        };
        let text_of = |read: fn(&CalendarEventCardVm) -> String| {
            existing.as_ref().map(read).unwrap_or_default()
        };
        let title = input(
            "Event title",
            text_of(|card| single_line(&card.summary)),
            cx,
        );
        let start_date = input("YYYY-MM-DD", format_iso_date(local_start.date()), cx);
        let start_time = input("09:00", start_clock, cx);
        let end_date = input("YYYY-MM-DD", format_iso_date(last_day), cx);
        let end_time = input("10:00", end_clock, cx);
        let location = input(
            "Add a location or meeting link",
            text_of(|card| single_line(card.location.as_deref().unwrap_or_default())),
            cx,
        );
        let description = text_of(|card| card.description.clone());
        let notes = cx.new(|cx| {
            let mut input = MultilineTextInput::new("Add notes", px(44.0), px(110.0), window, cx);
            input.set_text(&description, window, cx);
            input
        });
        let guest_list = existing
            .as_ref()
            .map(|card| guests_of(&card.attendees))
            .unwrap_or_default();
        let contacts = context.contacts.clone();
        let guests = cx.new(|cx| RecipientField::new("", contacts, guest_list, window, cx));

        let mut subscriptions: Vec<Subscription> = [
            &title,
            &start_date,
            &start_time,
            &end_date,
            &end_time,
            &location,
        ]
        .into_iter()
        .map(|field| cx.subscribe_in(field, window, Self::on_input_event))
        .collect();
        subscriptions.push(cx.subscribe_in(&guests, window, Self::on_guests_event));
        subscriptions.push(cx.subscribe_in(&notes, window, Self::on_notes_event));

        let calendar_id = existing.as_ref().map(|card| card.calendar_id).or_else(|| {
            context
                .calendars
                .iter()
                .find(|calendar| calendar.is_primary)
                .or(context.calendars.first())
                .map(|calendar| calendar.id)
        });
        let rrule = existing.as_ref().and_then(|card| card.rrule_text.clone());

        let mut editor = Self {
            details_focus: cx.focus_handle(),
            context,
            existing,
            calendar_id,
            all_day,
            rrule,
            title,
            start_date,
            start_time,
            end_date,
            end_time,
            location,
            guests,
            notes,
            last_start: None,
            popover: None,
            closed_by_press: None,
            has_tried_to_save: false,
            error: None,
            _subscriptions: subscriptions,
        };
        editor.last_start = editor.typed_start(cx);
        editor
    }

    pub fn existing(&self) -> Option<&CalendarEventCardVm> {
        self.existing.as_ref()
    }

    fn is_read_only(&self) -> bool {
        self.existing.as_ref().is_some_and(|card| !card.is_writable)
    }

    fn account(&self) -> Option<&Account> {
        let account_id = self
            .context
            .calendars
            .iter()
            .find(|calendar| Some(calendar.id) == self.calendar_id)
            .map(|calendar| calendar.account_id)
            .or_else(|| self.existing.as_ref().map(|card| card.account_id))?;
        self.context
            .accounts
            .iter()
            .find(|account| account.id == account_id)
    }

    /// The organizer, when it is someone else. Their event stays theirs: the guest list is
    /// fixed and edits only change this copy.
    fn foreign_organizer(&self) -> Option<&EmailAddress> {
        let card = self.existing.as_ref()?;
        let organizer = card.organizer.as_ref()?;
        let is_mine = card
            .attendees
            .iter()
            .any(|attendee| attendee.is_self && attendee.is_organizer)
            || self.account().is_some_and(|account| {
                account
                    .primary_email
                    .eq_ignore_ascii_case(&organizer.normalized_email())
            });
        (!is_mine).then_some(organizer)
    }

    fn tab_stops(&self, cx: &App) -> Vec<FocusHandle> {
        let mut stops = vec![
            self.title.focus_handle(cx),
            self.start_date.focus_handle(cx),
        ];
        if !self.all_day {
            stops.push(self.start_time.focus_handle(cx));
        }
        stops.push(self.end_date.focus_handle(cx));
        if !self.all_day {
            stops.push(self.end_time.focus_handle(cx));
        }
        stops.push(self.location.focus_handle(cx));
        if self.foreign_organizer().is_none() {
            stops.push(self.guests.focus_handle(cx));
        }
        stops.push(self.notes.focus_handle(cx));
        stops
    }

    fn focus_neighbor(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.popover = None;
        let stops = self.tab_stops(cx);
        let next = match stops.iter().position(|stop| stop.is_focused(window)) {
            Some(index) => (index as isize + step).rem_euclid(stops.len() as isize) as usize,
            None => 0,
        };
        stops[next].focus(window, cx);
        cx.notify();
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Cancelled => self.cancel(cx),
            TextInputEvent::Submitted(_) => self.confirm(window, cx),
            TextInputEvent::TabPressed => self.focus_neighbor(1, window, cx),
            TextInputEvent::BackTabPressed => self.focus_neighbor(-1, window, cx),
            TextInputEvent::Changed(_) => {
                self.error = None;
                if *input == self.start_date || *input == self.start_time {
                    self.carry_end_along(window, cx);
                }
                cx.notify();
            }
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn on_guests_event(
        &mut self,
        _: &Entity<RecipientField>,
        event: &RecipientFieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RecipientFieldEvent::Changed => {
                self.error = None;
                cx.notify();
            }
            RecipientFieldEvent::Advance => self.focus_neighbor(1, window, cx),
            RecipientFieldEvent::Retreat => self.focus_neighbor(-1, window, cx),
            RecipientFieldEvent::Cancelled => self.cancel(cx),
        }
    }

    fn on_notes_event(
        &mut self,
        _: &Entity<MultilineTextInput>,
        event: &MultilineInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MultilineInputEvent::Changed => cx.notify(),
            MultilineInputEvent::Cancelled => self.cancel(cx),
            MultilineInputEvent::TabPressed => self.focus_neighbor(1, window, cx),
            MultilineInputEvent::BackTabPressed => self.focus_neighbor(-1, window, cx),
            MultilineInputEvent::PastedFiles(_) => {}
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.close_popover(cx) {
            cx.emit(EventEditorEvent::Dismissed);
        }
    }

    /// Escape closes an open picker first, and the editor only after that.
    pub fn close_popover(&mut self, cx: &mut Context<Self>) -> bool {
        cx.notify();
        self.popover.take().is_some()
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.popover {
            Some(popover) if popover.kind == EditorPopover::Repeat => {
                let choice = self.repeat_choices(cx).into_iter().nth(popover.highlighted);
                if let Some(rrule) = choice {
                    self.choose_repeat(rrule, window, cx);
                }
            }
            Some(popover)
                if matches!(
                    popover.kind,
                    EditorPopover::StartTime | EditorPopover::EndTime
                ) =>
            {
                let time = time_choice(popover.highlighted);
                self.choose_time(popover.kind, time, window, cx);
            }
            _ => self.save(window, cx),
        }
    }

    fn date_in(&self, input: &Entity<TextInput>, cx: &App) -> Option<NaiveDate> {
        parse_iso_date(input.read(cx).text().trim())
    }

    fn time_in(&self, input: &Entity<TextInput>, cx: &App) -> Option<NaiveTime> {
        if self.all_day {
            Some(NaiveTime::MIN)
        } else {
            parse_clock_time(input.read(cx).text())
        }
    }

    fn typed_start(&self, cx: &App) -> Option<NaiveDateTime> {
        let date = self.date_in(&self.start_date, cx)?;
        Some(date.and_time(self.time_in(&self.start_time, cx)?))
    }

    fn typed_end(&self, cx: &App) -> Option<NaiveDateTime> {
        let date = self.date_in(&self.end_date, cx)?;
        Some(date.and_time(self.time_in(&self.end_time, cx)?))
    }

    fn carry_end_along(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(start) = self.typed_start(cx) else {
            return;
        };
        let Some(previous) = self.last_start.replace(start) else {
            return;
        };
        let had_length = |end: &NaiveDateTime| *end > previous || self.all_day && *end == previous;
        if let Some(end) = self.typed_end(cx).filter(had_length)
            && start != previous
        {
            self.write_end(end + (start - previous), window, cx);
        }
    }

    fn write_end(&mut self, end: NaiveDateTime, window: &mut Window, cx: &mut Context<Self>) {
        self.end_date.update(cx, |input, cx| {
            input.set_text(format_iso_date(end.date()), window, cx)
        });
        if !self.all_day {
            self.end_time.update(cx, |input, cx| {
                input.set_text(end.format("%H:%M").to_string(), window, cx)
            });
        }
    }

    /// UTC midnights for all-day events, like the backend expects.
    fn typed_span(&self, cx: &App) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let (start, end) = (self.typed_start(cx)?, self.typed_end(cx)?);
        if self.all_day {
            return Some((start.and_utc(), (end + Duration::days(1)).and_utc()));
        }
        let instant = |local: NaiveDateTime| {
            local_date_time_to_utc(local.date(), local.time(), self.context.tz)
        };
        Some((instant(start), instant(end)))
    }

    fn problems(&self, cx: &App) -> Vec<Problem> {
        let mut problems = Vec::new();
        if self.title.read(cx).text().trim().is_empty() {
            problems.push((EditorField::Title, "Add a title"));
        }
        if self.date_in(&self.start_date, cx).is_none() {
            problems.push((EditorField::Start, "Enter the date as YYYY-MM-DD"));
        } else if self.time_in(&self.start_time, cx).is_none() {
            problems.push((EditorField::Start, "Enter a time like 09:30"));
        }
        if self.date_in(&self.end_date, cx).is_none() {
            problems.push((EditorField::End, "Enter the date as YYYY-MM-DD"));
        } else if self.time_in(&self.end_time, cx).is_none() {
            problems.push((EditorField::End, "Enter a time like 10:00"));
        }
        if self.typed_span(cx).is_some_and(|(start, end)| end <= start) {
            problems.push((EditorField::End, "The event must end after it starts"));
        }
        let repeats_on_weekdays = self.rrule.as_deref() == RepeatPreset::Weekdays.rrule();
        if repeats_on_weekdays
            && self
                .typed_start(cx)
                .is_some_and(|start| is_weekend(start.date()))
        {
            problems.push((EditorField::Repeat, "Start on a day from Monday to Friday"));
        }
        let has_bad_guest = self
            .guests
            .read(cx)
            .recipients(cx)
            .iter()
            .any(|guest| !is_deliverable(guest));
        if has_bad_guest && self.foreign_organizer().is_none() {
            problems.push((EditorField::Guests, "Check the guest addresses"));
        }
        if self.calendar_id.is_none() {
            problems.push((EditorField::Calendar, "Choose a calendar"));
        }
        problems
    }

    /// Problems are held back while the user is still typing in the field they are about.
    fn visible_problem(
        &self,
        field: EditorField,
        problems: &[Problem],
        window: &Window,
        cx: &App,
    ) -> Option<&'static str> {
        let message = problems
            .iter()
            .find(|(problem_field, _)| *problem_field == field)
            .map(|(_, message)| *message)?;
        if self.has_tried_to_save {
            return Some(message);
        }
        let is_typing = |inputs: [&Entity<TextInput>; 2]| {
            inputs
                .iter()
                .any(|input| input.focus_handle(cx).is_focused(window))
        };
        let is_ready = match field {
            EditorField::Title | EditorField::Guests | EditorField::Calendar => false,
            EditorField::Repeat => true,
            EditorField::Start => !is_typing([&self.start_date, &self.start_time]),
            EditorField::End => {
                self.typed_end(cx).is_some() || !is_typing([&self.end_date, &self.end_time])
            }
        };
        is_ready.then_some(message)
    }

    /// The meeting link: one typed into the location or the notes, or one the provider attached.
    fn conference_url(&self, cx: &App) -> Option<String> {
        let typed = extract_conference_url(&[
            Some(self.location.read(cx).text()),
            Some(self.notes.read(cx).text()),
        ]);
        typed.or_else(|| {
            let card = self.existing.as_ref()?;
            let from_text =
                extract_conference_url(&[card.location.as_deref(), Some(&card.description)]);
            card.conference_url
                .clone()
                .filter(|url| from_text.as_ref() != Some(url))
        })
    }

    fn request(&self, cx: &App) -> Option<CalendarEventUpsertRequest> {
        let calendar_id = self.calendar_id?;
        let account_id = self.account()?.id;
        let (start_utc, end_utc) = self.typed_span(cx)?;
        let original = self
            .existing
            .as_ref()
            .map(|card| card.upsert_request(self.context.tz));
        // A field shows a tidied copy of the text. As long as nobody edits it, the stored text
        // goes back unchanged.
        let unless_same =
            |typed: &str, shown: fn(&str) -> String, original: Option<&str>| match original {
                Some(original) if shown(original).trim() == typed.trim() => original.to_string(),
                _ => typed.trim().to_string(),
            };
        let original_text = |read: fn(&CalendarEventUpsertRequest) -> Option<&str>| {
            original.as_ref().and_then(read)
        };
        let location = unless_same(
            self.location.read(cx).text(),
            single_line,
            original_text(|request| request.location.as_deref()),
        );
        Some(CalendarEventUpsertRequest {
            account_id,
            calendar_id,
            existing: self.existing.as_ref().map(CalendarEventCardVm::event_ref),
            scope: RecurrenceScope::EntireSeries,
            summary: unless_same(
                self.title.read(cx).text(),
                single_line,
                original_text(|request| Some(&request.summary)),
            ),
            description: unless_same(
                self.notes.read(cx).text(),
                str::to_string,
                original_text(|request| Some(&request.description)),
            ),
            location: (!location.trim().is_empty()).then_some(location),
            conference_url: self.conference_url(cx),
            start_utc,
            end_utc,
            is_all_day: self.all_day,
            rrule: self.rrule.clone(),
            guests: self.guests.read(cx).recipients(cx),
        })
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_read_only() {
            return;
        }
        self.has_tried_to_save = true;
        cx.notify();
        if let Some((field, _)) = self.problems(cx).first() {
            let handle = match field {
                EditorField::Start => self.start_date.focus_handle(cx),
                EditorField::End if self.all_day => self.end_date.focus_handle(cx),
                EditorField::End => self.end_time.focus_handle(cx),
                EditorField::Guests => self.guests.focus_handle(cx),
                EditorField::Title | EditorField::Repeat | EditorField::Calendar => {
                    self.title.focus_handle(cx)
                }
            };
            handle.focus(window, cx);
            return;
        }
        let Some(request) = self.request(cx) else {
            return;
        };
        let is_unchanged = self
            .existing
            .as_ref()
            .is_some_and(|card| card.upsert_request(self.context.tz) == request);
        cx.emit(if is_unchanged {
            EventEditorEvent::Dismissed
        } else {
            EventEditorEvent::Save(Box::new(request))
        });
    }

    pub fn show_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(message.into());
        cx.notify();
    }

    /// Whether the press behind `click` already closed a popover.
    pub fn click_closed_popover(&self, click: &ClickEvent) -> bool {
        self.popover_closed_by(click).is_some()
    }

    fn popover_closed_by(&self, click: &ClickEvent) -> Option<EditorPopover> {
        let (kind, pressed_at) = self.closed_by_press?;
        let ClickEvent::Mouse(click) = click else {
            return None;
        };
        (click.down.position == pressed_at).then_some(kind)
    }

    fn toggle_popover(&mut self, kind: EditorPopover, click: &ClickEvent, cx: &mut Context<Self>) {
        let was_open = self.popover_closed_by(click) == Some(kind)
            || self.popover.as_ref().is_some_and(|open| open.kind == kind);
        self.popover = None;
        cx.notify();
        if was_open {
            return;
        }
        let shown_date = match kind {
            EditorPopover::EndDate => self.date_in(&self.end_date, cx),
            _ => self.date_in(&self.start_date, cx),
        }
        .unwrap_or_else(|| self.today());
        let highlighted = match kind {
            EditorPopover::StartTime => self.time_index(&self.start_time, cx),
            EditorPopover::EndTime => self.time_index(&self.end_time, cx),
            EditorPopover::Repeat => self
                .repeat_choices(cx)
                .iter()
                .position(|choice| *choice == self.rrule)
                .unwrap_or(0),
            EditorPopover::StartDate | EditorPopover::EndDate => 0,
        };
        let scroll = ScrollHandle::new();
        scroll.scroll_to_top_of_item(highlighted.saturating_sub(2));
        self.popover = Some(OpenPopover {
            kind,
            month: (shown_date.year(), shown_date.month()),
            highlighted,
            scroll,
        });
    }

    fn time_index(&self, input: &Entity<TextInput>, cx: &App) -> usize {
        let time = parse_clock_time(input.read(cx).text()).unwrap_or(NaiveTime::MIN);
        ((time - NaiveTime::MIN).num_minutes() / TIME_CHOICE_MINUTES) as usize
    }

    fn move_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        let repeat_count = self.repeat_choices(cx).len();
        let Some(popover) = &mut self.popover else {
            return;
        };
        let count = match popover.kind {
            EditorPopover::Repeat => repeat_count,
            EditorPopover::StartTime | EditorPopover::EndTime => TIME_CHOICES as usize,
            EditorPopover::StartDate | EditorPopover::EndDate => return,
        };
        popover.highlighted = popover
            .highlighted
            .saturating_add_signed(step)
            .min(count - 1);
        popover.scroll.scroll_to_item(popover.highlighted);
        cx.notify();
    }

    fn today(&self) -> NaiveDate {
        Utc::now().with_timezone(&self.context.tz).date_naive()
    }

    fn page_month(&mut self, step: i32, cx: &mut Context<Self>) {
        if let Some(popover) = &mut self.popover {
            let (year, month) = popover.month;
            popover.month = shift_year_month(year, month, step);
            cx.notify();
        }
    }

    fn choose_date(
        &mut self,
        kind: EditorPopover,
        date: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = if kind == EditorPopover::StartDate {
            self.start_date.clone()
        } else {
            self.end_date.clone()
        };
        input.update(cx, |input, cx| input.set_text(date, window, cx));
        self.popover = None;
        input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn choose_time(
        &mut self,
        kind: EditorPopover,
        time: NaiveTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = if kind == EditorPopover::StartTime {
            self.start_time.clone()
        } else {
            self.end_time.clone()
        };
        input.update(cx, |input, cx| {
            input.set_text(time.format("%H:%M").to_string(), window, cx)
        });
        self.popover = None;
        input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// The presets, plus the event's own rule when no preset means the same.
    fn repeat_choices(&self, cx: &App) -> Vec<Option<String>> {
        let start = self.repeat_start(cx);
        let mut choices: Vec<Option<String>> = RepeatPreset::ALL
            .into_iter()
            .map(|preset| preset.rrule().map(str::to_string))
            .collect();
        let own_rules = [
            self.existing
                .as_ref()
                .and_then(|card| card.rrule_text.clone()),
            self.rrule.clone(),
        ];
        for own_rule in own_rules.into_iter().flatten() {
            match RepeatPreset::matching(Some(&own_rule), start) {
                Some(preset) => {
                    let index = RepeatPreset::ALL
                        .iter()
                        .position(|other| *other == preset)
                        .unwrap_or(0);
                    choices[index] = Some(own_rule);
                }
                None if !choices.contains(&Some(own_rule.clone())) => {
                    choices.push(Some(own_rule));
                }
                None => {}
            }
        }
        choices
    }

    fn repeat_start(&self, cx: &App) -> NaiveDate {
        self.date_in(&self.start_date, cx)
            .unwrap_or_else(|| self.today())
    }

    fn choose_repeat(
        &mut self,
        rrule: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = self.repeat_start(cx);
        let starts_too_late =
            rrule.as_deref() == RepeatPreset::Weekdays.rrule() && is_weekend(start);
        self.rrule = rrule;
        self.popover = None;
        self.error = None;
        if starts_too_late {
            let days_to_monday = 7 - i64::from(start.weekday().num_days_from_monday());
            let monday = format_iso_date(start + Duration::days(days_to_monday));
            self.start_date
                .update(cx, |input, cx| input.set_text(monday, window, cx));
        }
        cx.notify();
    }

    fn toggle_all_day(&mut self, cx: &mut Context<Self>) {
        self.all_day = !self.all_day;
        self.popover = None;
        self.error = None;
        self.last_start = self.typed_start(cx);
        cx.notify();
    }

    fn render_label(&self, label: &'static str, cx: &App) -> gpui::Div {
        div()
            .w(px(LABEL_WIDTH))
            .h(px(ControlHeight::SM))
            .flex_shrink_0()
            .flex()
            .items_center()
            .text_size(px(TypeScale::XS))
            .text_color(cx.noon().colors.text_3)
            .child(label)
    }

    fn render_row(
        &self,
        label: &'static str,
        control: impl IntoElement,
        problem: Option<&'static str>,
        cx: &App,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        div()
            .flex()
            .items_start()
            .gap(px(LABEL_GAP))
            .child(self.render_label(label, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h(px(ControlHeight::SM))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(4.0))
                    .child(control)
                    .children(problem.map(|problem| {
                        div()
                            .debug_selector(move || format!("event-problem-{label}"))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.danger.text)
                            .child(
                                Icon::new(IconName::AlertCircle)
                                    .size(12.0)
                                    .color(colors.danger.text),
                            )
                            .child(problem)
                    })),
            )
    }

    fn render_popover(
        &self,
        kind: EditorPopover,
        width: f32,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        deferred(
            anchored()
                .offset(point(px(0.0), px(4.0)))
                .snap_to_window_with_margin(px(8.0))
                .child(
                    div()
                        .occlude()
                        .on_mouse_down_out(cx.listener(
                            move |this, press: &MouseDownEvent, _, cx| {
                                this.closed_by_press = Some((kind, press.position));
                                this.close_popover(cx);
                            },
                        ))
                        .child(PopoverSurface::new().width(width).child(content)),
                ),
        )
        .with_priority(70)
        .into_any_element()
    }

    /// A text field with a button inside it that opens a picker.
    fn render_picker_field(
        &self,
        kind: EditorPopover,
        input: &Entity<TextInput>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (id, icon, tooltip) = match kind {
            EditorPopover::StartDate => {
                ("event-pick-start-date", IconName::Calendar, "Pick a date")
            }
            EditorPopover::EndDate => ("event-pick-end-date", IconName::Calendar, "Pick a date"),
            EditorPopover::StartTime => ("event-pick-start-time", IconName::Clock, "Pick a time"),
            _ => ("event-pick-end-time", IconName::Clock, "Pick a time"),
        };
        let popover =
            self.popover
                .as_ref()
                .filter(|open| open.kind == kind)
                .map(|open| match kind {
                    EditorPopover::StartDate | EditorPopover::EndDate => {
                        self.render_date_picker(open, cx)
                    }
                    _ => self.render_time_choices(open, cx),
                });
        div()
            .child(
                div()
                    .relative()
                    .w(px(width))
                    .font_features(tabular_nums())
                    .child(input.clone())
                    .child(
                        div()
                            .debug_selector(move || id.to_string())
                            .absolute()
                            .top(px(3.0))
                            .right(px(3.0))
                            .child(
                                IconButton::new(id, icon)
                                    .size(24.0)
                                    .icon_size(13.0)
                                    .tooltip(tooltip)
                                    .on_click(cx.listener(move |this, click, _, cx| {
                                        this.toggle_popover(kind, click, cx)
                                    })),
                            ),
                    ),
            )
            .children(popover)
            .into_any_element()
    }

    fn render_date_picker(&self, open: &OpenPopover, cx: &mut Context<Self>) -> AnyElement {
        let kind = open.kind;
        let start = self.date_in(&self.start_date, cx).map(format_iso_date);
        let end = self.date_in(&self.end_date, cx).map(format_iso_date);
        let (value, earliest) = if kind == EditorPopover::StartDate {
            (start.clone(), None)
        } else {
            (end.clone(), start.clone())
        };
        let today = self.today();
        let picked = cx.entity();
        let panel = DatePickerPanel::new("event-date-picker", format_iso_date(today))
            .value(value)
            .range(start, end)
            .min_date(earliest)
            .visible_month(open.month.0, open.month.1)
            .show_quick_picks(kind == EditorPopover::StartDate)
            .clearable(false)
            .on_pick(move |date, window, cx| {
                picked.update(cx, |this, cx| this.choose_date(kind, date, window, cx))
            })
            .on_prev_month(cx.listener(|this, _: &ClickEvent, _, cx| this.page_month(-1, cx)))
            .on_next_month(cx.listener(|this, _: &ClickEvent, _, cx| this.page_month(1, cx)))
            .on_today_month(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if let Some(popover) = &mut this.popover {
                    popover.month = (today.year(), today.month());
                    cx.notify();
                }
            }));
        self.render_popover(kind, 280.0, panel, cx)
    }

    fn render_time_choices(&self, open: &OpenPopover, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let kind = open.kind;
        let start = self.typed_start(cx);
        let end_date = self.date_in(&self.end_date, cx);
        let rows: Vec<AnyElement> = (0..TIME_CHOICES as usize)
            .map(|index| {
                let time = time_choice(index);
                let duration = (kind == EditorPopover::EndTime)
                    .then(|| Some(end_date?.and_time(time) - start?))
                    .flatten()
                    .filter(|duration| *duration > Duration::zero());
                div()
                    .id(("event-time", index))
                    .h(px(TIME_CHOICE_HEIGHT))
                    .flex_shrink_0()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded(px(Radius::SM))
                    .text_size(px(TypeScale::SM))
                    .font_features(tabular_nums())
                    .cursor_pointer()
                    .when(index == open.highlighted, |el| {
                        el.bg(colors.surface_2).font_weight(FontWeight::MEDIUM)
                    })
                    .hover(|style| style.bg(colors.surface_2))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.choose_time(kind, time, window, cx)
                    }))
                    .child(time.format("%H:%M").to_string())
                    .children(duration.map(|duration| {
                        div()
                            .text_size(px(TypeScale::XS))
                            .font_weight(FontWeight::REGULAR)
                            .text_color(colors.text_3)
                            .child(format_duration_en(duration.num_minutes()))
                    }))
                    .into_any_element()
            })
            .collect();
        let list = div()
            .id("event-time-choices")
            .h(px(TIME_CHOICE_HEIGHT * 7.0))
            .overflow_y_scroll()
            .track_scroll(&open.scroll)
            .flex()
            .flex_col()
            .children(rows);
        self.render_popover(kind, 200.0, list, cx)
    }

    fn render_starts(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let start_date =
            self.render_picker_field(EditorPopover::StartDate, &self.start_date, 136.0, cx);
        let start_time = (!self.all_day).then(|| {
            self.render_picker_field(EditorPopover::StartTime, &self.start_time, 96.0, cx)
        });
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(start_date)
            .children(start_time)
            .child(self.render_weekday(&self.start_date, cx))
            .child(div().flex_1())
            .child(
                div()
                    .debug_selector(|| "event-all-day-switch".to_string())
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child("All day")
                    .child(Switch::new("event-all-day").checked(self.all_day).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_all_day(cx)),
                    )),
            )
    }

    fn render_ends(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let end_date = self.render_picker_field(EditorPopover::EndDate, &self.end_date, 136.0, cx);
        let end_time = (!self.all_day)
            .then(|| self.render_picker_field(EditorPopover::EndTime, &self.end_time, 96.0, cx));
        let length = self
            .typed_span(cx)
            .filter(|(start, end)| end > start)
            .map(|(start, end)| {
                let duration = end - start;
                match (self.all_day, duration.num_days()) {
                    (true, 1) => "1 day".to_string(),
                    (true, days) => format!("{days} days"),
                    (false, _) => format_duration_en(duration.num_minutes()),
                }
            });
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(end_date)
            .children(end_time)
            .child(self.render_weekday(&self.end_date, cx))
            .children(length.map(|length| {
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(length)
            }))
    }

    fn render_weekday(&self, input: &Entity<TextInput>, cx: &App) -> gpui::Div {
        let weekday = self
            .date_in(input, cx)
            .map(|date| date.format("%a").to_string());
        div()
            .w(px(28.0))
            .text_size(px(TypeScale::XS))
            .text_color(cx.noon().colors.text_3)
            .children(weekday)
    }

    fn render_repeat(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let start = self.repeat_start(cx);
        let tz = self.context.tz;
        let menu = self
            .popover
            .as_ref()
            .filter(|open| open.kind == EditorPopover::Repeat)
            .map(|open| {
                let rows: Vec<MenuItem> = self
                    .repeat_choices(cx)
                    .into_iter()
                    .enumerate()
                    .map(|(index, choice)| {
                        let is_chosen = choice == self.rrule;
                        let label = repeat_label(choice.as_deref(), start, tz);
                        let row = MenuItem::new(("event-repeat-choice", index), label)
                            .active(index == open.highlighted)
                            .selected(is_chosen)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.choose_repeat(choice.clone(), window, cx)
                            }));
                        if is_chosen {
                            row.trailing(Icon::new(IconName::Check).size(14.0).color(colors.text_1))
                        } else {
                            row
                        }
                    })
                    .collect();
                self.render_popover(
                    EditorPopover::Repeat,
                    260.0,
                    div().flex().flex_col().children(rows),
                    cx,
                )
            });
        div()
            .child(
                div()
                    .id("event-repeat")
                    .debug_selector(|| "event-repeat".to_string())
                    .h(px(ControlHeight::SM))
                    .w(px(240.0))
                    .pl(px(10.0))
                    .pr(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(if menu.is_some() {
                        colors.ring_color
                    } else {
                        colors.input
                    })
                    .bg(colors.input_bg)
                    .text_size(px(TypeScale::SM))
                    .cursor_pointer()
                    .hover(|style| style.border_color(colors.border_strong))
                    .on_click(cx.listener(|this, click, _, cx| {
                        this.toggle_popover(EditorPopover::Repeat, click, cx)
                    }))
                    .child(div().min_w_0().truncate().child(repeat_label(
                        self.rrule.as_deref(),
                        start,
                        tz,
                    )))
                    .child(
                        Icon::new(IconName::ChevronsUpDown)
                            .size(13.0)
                            .color(colors.text_3),
                    ),
            )
            .children(menu)
    }

    fn render_boxed(&self, is_focused: bool, content: impl IntoElement, cx: &App) -> gpui::Div {
        let colors = cx.noon().colors;
        div()
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(if is_focused {
                colors.ring_color
            } else {
                colors.input
            })
            .bg(colors.input_bg)
            .px(px(10.0))
            .py(px(5.0))
            .child(content)
    }

    fn render_guests(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        if self.foreign_organizer().is_some() {
            return self.render_guest_list(cx);
        }
        let is_focused = self.guests.focus_handle(cx).is_focused(window);
        let sends_invitations = self
            .account()
            .is_some_and(|account| account.cal_capabilities.supports_caldav_auto_schedule);
        let has_guests = !self.guests.read(cx).recipients(cx).is_empty();
        let hint = if sends_invitations {
            "Your calendar server emails the guests."
        } else {
            "Pigeon emails the guests when you save."
        };
        // The field reserves room for a label of its own, which this form draws itself.
        let shows_placeholder = !has_guests && !is_focused;
        let field = div()
            .relative()
            .overflow_hidden()
            .child(
                div()
                    .ml(px(-RECIPIENT_LABEL_WIDTH))
                    .child(self.guests.clone()),
            )
            .when(shows_placeholder, |el| {
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .text_size(px(TypeScale::SM))
                        .text_color(colors.text_3)
                        .child("Add guests by name or email"),
                )
            });
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(self.render_boxed(is_focused, field, cx).py(px(2.0)))
            .when(has_guests, |el| {
                el.child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(hint),
                )
            })
    }

    fn render_guest_list(&self, cx: &App) -> gpui::Div {
        let colors = cx.noon().colors;
        let attendees = self
            .existing
            .as_ref()
            .map(|card| card.attendees.as_slice())
            .unwrap_or_default();
        let rows = attendees.iter().map(|attendee| {
            let name = attendee
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| attendee.email.clone());
            let status = match (attendee.is_organizer, attendee.partstat) {
                (true, _) => "Organizer",
                (false, RsvpStatus::Accepted) => "Going",
                (false, RsvpStatus::Tentative) => "Maybe",
                (false, RsvpStatus::Declined) => "Not going",
                (false, RsvpStatus::NeedsAction) => "No reply yet",
            };
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .text_size(px(TypeScale::SM))
                .child(div().min_w_0().truncate().child(name))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(status),
                )
        });
        div()
            .py(px(5.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .children(rows)
    }

    fn render_meeting_link(&self, url: String, cx: &App) -> gpui::Div {
        let colors = cx.noon().colors;
        let shown = url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string();
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div().debug_selector(|| "event-join".to_string()).child(
                    Button::outline("event-join", "Join")
                        .size(ButtonSize::Xs)
                        .leading_icon(IconName::External)
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                ),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(shown),
            )
    }

    fn render_calendar_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let chip = |name: SharedString, color_hex: u32, is_selected: bool| {
            div()
                .h(px(26.0))
                .px(px(10.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .rounded(px(Radius::FULL))
                .border_1()
                .border_color(if is_selected {
                    colors.border_strong
                } else {
                    colors.border
                })
                .when(is_selected, |el| el.bg(colors.surface_2))
                .text_size(px(TypeScale::XS))
                .text_color(if is_selected {
                    colors.text_1
                } else {
                    colors.text_2
                })
                .child(Dot::project(ProjectHue::from_hex(color_hex)).size(8.0))
                .child(name)
        };
        // Moving an event with guests to another calendar would cancel it for them.
        if let Some(card) = self.existing.as_ref()
            && !card.attendees.is_empty()
        {
            return div()
                .flex()
                .child(chip(
                    card.calendar_name.clone().into(),
                    card.calendar_color_hex,
                    true,
                ))
                .into_any_element();
        }
        let chips = self.context.calendars.iter().map(|calendar| {
            let id = calendar.id;
            chip(
                calendar.display_name.clone().into(),
                calendar.color_hex,
                Some(id) == self.calendar_id,
            )
            .id(SharedString::from(format!("event-calendar-{id}")))
            .debug_selector(move || format!("event-calendar-{id}"))
            .cursor_pointer()
            .hover(|style| style.border_color(colors.border_strong))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.calendar_id = Some(id);
                cx.notify();
            }))
        });
        div()
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .children(chips)
            .into_any_element()
    }

    fn render_form(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let problems = self.problems(cx);
        let problem = |field| self.visible_problem(field, &problems, window, cx);
        let (title_problem, start_problem, end_problem) = (
            problem(EditorField::Title),
            problem(EditorField::Start),
            problem(EditorField::End),
        );
        let (repeat_problem, guests_problem, calendar_problem) = (
            problem(EditorField::Repeat),
            problem(EditorField::Guests),
            problem(EditorField::Calendar),
        );
        let starts = self.render_starts(cx);
        let ends = self.render_ends(cx);
        let repeat = self.render_repeat(cx);
        let guests = self.render_guests(window, cx);
        let calendar = self.render_calendar_picker(cx);
        let meeting = self
            .conference_url(cx)
            .map(|url| self.render_meeting_link(url, cx));
        let is_writing_notes = self.notes.focus_handle(cx).is_focused(window);
        let notes = self.render_boxed(is_writing_notes, self.notes.clone(), cx);

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(self.render_row("Title", self.title.clone(), title_problem, cx))
            .child(self.render_row("Starts", starts, start_problem, cx))
            .child(self.render_row("Ends", ends, end_problem, cx))
            .child(self.render_row("Repeat", repeat, repeat_problem, cx))
            .child(self.render_row("Location", self.location.clone(), None, cx))
            .children(meeting.map(|meeting| self.render_row("Meeting", meeting, None, cx)))
            .child(self.render_row("Guests", guests, guests_problem, cx))
            .child(self.render_row("Calendar", calendar, calendar_problem, cx))
            .child(self.render_row("Notes", notes, None, cx))
    }

    fn render_details(&self, card: &CalendarEventCardVm, cx: &mut Context<Self>) -> gpui::Div {
        let tz = self.context.tz;
        let when = format_event_span(card.start_utc, card.end_utc, card.is_all_day, tz);
        let rows = [
            ("When", Some(when)),
            (
                "Repeats",
                card.rrule_text
                    .as_deref()
                    .map(|rule| summarize_rrule(rule, tz)),
            ),
            ("Location", card.location.clone()),
            ("Calendar", Some(card.calendar_name.clone())),
            (
                "Notes",
                Some(card.description.clone()).filter(|notes| !notes.trim().is_empty()),
            ),
        ];
        let meeting = card
            .conference_url
            .clone()
            .map(|url| self.render_meeting_link(url, cx));
        let guests = (!card.attendees.is_empty()).then(|| self.render_guest_list(cx));
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .text_size(px(TypeScale::SM))
            .font_features(tabular_nums())
            .child(
                div()
                    .pb(px(6.0))
                    .text_size(px(TypeScale::LG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(card.summary.clone()),
            )
            .children(rows.into_iter().filter_map(|(label, value)| {
                value.map(|value| self.render_row(label, value, None, cx))
            }))
            .children(meeting.map(|meeting| self.render_row("Meeting", meeting, None, cx)))
            .children(guests.map(|guests| self.render_row("Guests", guests, None, cx)))
    }

    fn render_rsvp(&self, status: RsvpStatus, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let organizer = self
            .foreign_organizer()
            .map(|organizer| organizer.display_label().to_string());
        let choice =
            |id: &'static str, label: &'static str, response: RsvpStatus| {
                let button = if status == response {
                    Button::primary(id, label)
                } else {
                    Button::outline(id, label)
                };
                button.size(ButtonSize::Sm).on_click(cx.listener(
                    move |_, _: &ClickEvent, _, cx| cx.emit(EventEditorEvent::Respond(response)),
                ))
            };

        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(choice("rsvp-accept", "Accept", RsvpStatus::Accepted))
            .child(choice("rsvp-maybe", "Maybe", RsvpStatus::Tentative))
            .child(choice("rsvp-decline", "Decline", RsvpStatus::Declined))
            .when_some(organizer, |el, organizer| {
                el.child(
                    div()
                        .ml(px(6.0))
                        .min_w_0()
                        .truncate()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(format!("from {organizer}")),
                )
            })
    }

    fn render_footer_note(&self, cx: &App) -> Option<gpui::Div> {
        let colors = cx.noon().colors;
        let (icon, note) = if self.is_read_only() {
            (IconName::Lock, "Read-only calendar")
        } else {
            self.foreign_organizer()?;
            (IconName::Info, "Edits change only your copy")
        };
        Some(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .child(Icon::new(icon).size(12.0).color(colors.text_3))
                .child(div().min_w_0().truncate().child(note)),
        )
    }
}

impl Focusable for EventEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.is_read_only() {
            self.details_focus.clone()
        } else {
            self.title.focus_handle(cx)
        }
    }
}

impl Render for EventEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let read_only = self.is_read_only();
        let heading = match (&self.existing, read_only) {
            (None, _) => "New event",
            (Some(_), true) => "Event details",
            (Some(_), false) => "Edit event",
        };
        let can_delete = self.existing.is_some() && !read_only;
        let body_height =
            (window.viewport_size().height - px(EDITOR_CHROME_HEIGHT)).max(px(MIN_BODY_HEIGHT));

        let fields = match (&self.existing, read_only) {
            (Some(card), true) => self.render_details(card, cx),
            _ => self.render_form(window, cx),
        };
        let rsvp = self
            .existing
            .as_ref()
            .and_then(invited_status)
            .map(|status| self.render_rsvp(status, cx).into_any_element());
        let body = fields
            .children(rsvp.map(|rsvp| self.render_row("Going?", rsvp, None, cx)))
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .debug_selector(|| "event-error".to_string())
                        .pl(px(LABEL_WIDTH + LABEL_GAP))
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.danger.text)
                        .child(error),
                )
            });

        let footer =
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(20.0))
                .py(px(12.0))
                .border_t_1()
                .border_color(colors.border)
                .when(can_delete, |el| {
                    el.child(
                        Button::danger_ghost("event-delete", "Delete")
                            .size(ButtonSize::Sm)
                            .leading_icon(IconName::Trash)
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(EventEditorEvent::Delete)
                            })),
                    )
                })
                .children(self.render_footer_note(cx))
                .child(div().flex_1())
                .child(
                    Button::ghost("event-cancel", if read_only { "Close" } else { "Cancel" })
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            cx.emit(EventEditorEvent::Dismissed)
                        })),
                )
                .when(!read_only, |el| {
                    el.child(
                        Button::primary("event-save", "Save")
                            .size(ButtonSize::Sm)
                            .kbd("↵")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save(window, cx)
                            })),
                    )
                });

        div()
            .key_context(format!("{CTX_POPOVER} {CTX_EVENT_EDITOR}").as_str())
            .track_focus(&self.details_focus)
            .w_full()
            .flex()
            .justify_center()
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.confirm(window, cx)))
            .on_action(
                cx.listener(|this, _: &InputTab, window, cx| this.focus_neighbor(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &InputBackTab, window, cx| {
                    this.focus_neighbor(-1, window, cx)
                }),
            )
            .child(
                ModalSurface::new()
                    .max_width(580.0)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(px(20.0))
                            .pt(px(16.0))
                            .pb(px(12.0))
                            .child(
                                div()
                                    .text_size(px(TypeScale::BASE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(heading),
                            )
                            .child(
                                IconButton::new("event-close", IconName::X)
                                    .size(28.0)
                                    .icon_size(14.0)
                                    .tooltip("Close")
                                    .shortcut("esc")
                                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                        cx.emit(EventEditorEvent::Dismissed)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("event-editor-body")
                            .max_h(body_height)
                            .overflow_y_scroll()
                            .px(px(20.0))
                            .pt(px(2.0))
                            .pb(px(16.0))
                            .child(body),
                    )
                    .child(footer),
            )
    }
}

/// Providers put line breaks into addresses. A single-line field cannot show them.
fn single_line(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join(", ")
}

fn is_weekend(date: NaiveDate) -> bool {
    matches!(date.weekday(), Weekday::Sat | Weekday::Sun)
}

fn time_choice(index: usize) -> NaiveTime {
    NaiveTime::MIN + Duration::minutes(index as i64 * TIME_CHOICE_MINUTES)
}

pub(crate) fn parse_clock_time(text: &str) -> Option<NaiveTime> {
    let lower = text.trim().to_ascii_lowercase();
    let (digits, meridiem) = if let Some(rest) = lower.strip_suffix("pm") {
        (rest.trim(), Some(12))
    } else if let Some(rest) = lower.strip_suffix("am") {
        (rest.trim(), Some(0))
    } else {
        (lower.as_str(), None)
    };
    let (hour, minute): (u32, u32) = match digits.split_once([':', '.']) {
        Some((hour, minute)) => (hour.parse().ok()?, minute.parse().ok()?),
        None if digits.len() > 2 => {
            let (hour, minute) = digits.split_at(digits.len() - 2);
            (hour.parse().ok()?, minute.parse().ok()?)
        }
        None => (digits.parse().ok()?, 0),
    };
    let hour = match meridiem {
        Some(offset) if (1..=12).contains(&hour) => hour % 12 + offset,
        Some(_) => return None,
        None => hour,
    };
    NaiveTime::from_hms_opt(hour, minute, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_clock_formats() {
        let at = |hour, minute| NaiveTime::from_hms_opt(hour, minute, 0);
        assert_eq!(parse_clock_time("09:30"), at(9, 30));
        assert_eq!(parse_clock_time("1430"), at(14, 30));
        assert_eq!(parse_clock_time("9"), at(9, 0));
        assert_eq!(parse_clock_time("2:15 pm"), at(14, 15));
        assert_eq!(parse_clock_time("12am"), at(0, 0));
        assert_eq!(parse_clock_time("12pm"), at(12, 0));
        assert_eq!(parse_clock_time("25:00"), None);
        assert_eq!(parse_clock_time("13pm"), None);
    }
}
