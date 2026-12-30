use std::rc::Rc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc, Weekday};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, Subscription,
    Window, anchored, deferred, div, point, prelude::*, px,
};
use noon::utils::dates::{format_duration_en, format_iso_date, parse_iso_date};
use noon::{
    Button, ButtonSize, ControlHeight, DatePickerPanel, Dot, FontWeight, Icon, IconButton,
    IconName, MotionDuration, MotionExt, NoonAppExt, PopoverSurface, ProjectHue, Radius,
    SETTLE_RISE_PX, Switch, TypeScale, shift_year_month, tabular_nums,
};
use pigeon_core::ical::{Tz, clamp_calendar_range, extract_conference_url, local_date_time_to_utc};
use pigeon_core::itip::normalize_calendar_address;
use pigeon_core::model::{
    Account, Calendar, CalendarId, ContactFrecency, EmailAddress, RecurrenceScope, RsvpStatus,
};
use pigeon_core::recurrence::guests_of;

use crate::account_identity::person_label;
use crate::actions::{
    CTX_EVENT_EDITOR, CTX_POPOVER, ConfirmItem, InputBackTab, InputTab, NextControl, PrevControl,
    SaveEvent, SelectNextItem, SelectPrevItem,
};
use crate::bridge::{CalendarEventCardVm, CalendarEventUpsertRequest};
use crate::calendar_menu::invited_status;
use crate::calendar_recurrence::{RepeatPreset, repeat_label};
use crate::chrome::window_titlebar;
use crate::event_details::{note_own_answer, render_guest_rows};
use crate::event_prefill::EventPrefill;
use crate::event_reminders::ReminderChoice;
use crate::external_urls::open_external_web_url;
use crate::local_time::local_time;
use crate::multiline_input::{MultilineInputEvent, MultilineTextInput};
use crate::preferences::WeekStart;
use crate::recipient_field::{RecipientField, RecipientFieldEvent, is_deliverable};
use crate::rsvp::{RsvpControl, answer_sentence, rsvp_badge};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::shortcuts;
use crate::text_input::{TextInput, TextInputEvent};

const SIDE_PADDING: f32 = 20.0;
const LABEL_WIDTH: f32 = 72.0;
const LABEL_GAP: f32 = 12.0;
const DATE_FIELD_WIDTH: f32 = 132.0;
const TIME_FIELD_WIDTH: f32 = 92.0;
const TIME_CHOICE_MINUTES: i64 = 15;
const TIME_CHOICES: i64 = 24 * 60 / TIME_CHOICE_MINUTES;
const TIME_CHOICE_HEIGHT: f32 = 30.0;

pub enum EventEditorTarget {
    /// All-day events run from one local midnight to another.
    Create {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        is_all_day: bool,
    },
    /// A new event that AI filled in.
    Prefilled(Box<EventPrefill>),
    Edit(Box<CalendarEventCardVm>),
}

/// The text that the fields start with.
#[derive(Default)]
struct FirstTexts {
    title: String,
    location: String,
    notes: String,
    guests: Vec<EmailAddress>,
}

pub enum EventEditorEvent {
    Dismissed,
    Save {
        /// `None` when only the reminder changed.
        request: Option<Box<CalendarEventUpsertRequest>>,
        reminder: ReminderChoice,
    },
    Delete,
    Respond(RsvpStatus),
}

/// What the editor needs to know about the mailbox and the settings.
pub struct EventEditorContext {
    pub tz: Tz,
    pub accounts: Vec<Account>,
    pub calendars: Vec<Calendar>,
    /// Where new events go. `None` takes the primary calendar.
    pub default_calendar: Option<CalendarId>,
    pub contacts: Rc<[ContactFrecency]>,
    pub reminder: ReminderChoice,
    /// What happens without a choice, such as "10 minutes before".
    pub default_reminder: String,
    pub week_start: WeekStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorPopover {
    StartDate,
    EndDate,
    StartTime,
    EndTime,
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

/// Everything the user can change, to tell whether closing would lose something.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FormContent {
    texts: [String; 7],
    guests: Vec<EmailAddress>,
    is_all_day: bool,
    rrule: Option<String>,
    calendar_id: Option<CalendarId>,
    reminder: ReminderChoice,
}

pub struct EventEditor {
    root_focus: FocusHandle,
    all_day_focus: FocusHandle,
    question_focus: FocusHandle,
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
    calendar: Entity<Select>,
    repeat: Entity<Select>,
    reminder: Entity<Select>,
    opened_with: Option<FormContent>,
    /// The field to go back to while the editor asks whether to discard the changes.
    asked_from: Option<FocusHandle>,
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
        let mut proposed_calendar = None;
        let (existing, texts, start, end, all_day) = match target {
            EventEditorTarget::Create {
                start,
                end,
                is_all_day,
            } => (None, FirstTexts::default(), start, end, is_all_day),
            EventEditorTarget::Prefilled(event) => {
                proposed_calendar = event.calendar_id;
                let texts = FirstTexts {
                    title: event.title,
                    location: event.location.unwrap_or_default(),
                    notes: event.notes,
                    guests: event.guests,
                };
                (None, texts, event.start, event.end, event.is_all_day)
            }
            EventEditorTarget::Edit(card) => {
                let texts = FirstTexts {
                    title: card.summary.clone(),
                    location: card.location.clone().unwrap_or_default(),
                    notes: card.description.clone(),
                    guests: guests_of(&card.attendees),
                };
                let (start, end, is_all_day) = (card.start_utc, card.end_utc, card.is_all_day);
                (Some(*card), texts, start, end, is_all_day)
            }
        };
        let (start, end) = clamp_calendar_range(start, end);
        let local_start = local_time(start, tz).naive_local();
        let local_end = local_time(end, tz).naive_local();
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

        let title = cx.new(|cx| {
            let mut input = TextInput::new("Add a title", window, cx).with_title_look();
            input.set_text(single_line(&texts.title), window, cx);
            input
        });
        let mut input = |placeholder: &str, text: String, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, window, cx);
                input.set_text(text, window, cx);
                input
            })
        };
        let start_date = input("YYYY-MM-DD", format_iso_date(local_start.date()), cx);
        let start_time = input("09:00", start_clock, cx);
        let end_date = input("YYYY-MM-DD", format_iso_date(last_day), cx);
        let end_time = input("10:00", end_clock, cx);
        let location = input(
            "Add a location or meeting link",
            single_line(&texts.location),
            cx,
        );
        let notes = cx.new(|cx| {
            let mut input = MultilineTextInput::new("Add notes", px(66.0), px(154.0), window, cx);
            input.set_text(&texts.notes, window, cx);
            input
        });
        let replies = existing
            .iter()
            .flat_map(|card| &card.attendees)
            .map(|attendee| (attendee.email.trim().to_lowercase(), attendee.partstat))
            .collect();
        let contacts = context.contacts.clone();
        let guests = cx.new(|cx| {
            RecipientField::new("", contacts, texts.guests, window, cx).with_replies(replies)
        });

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
            let calendars = &context.calendars;
            let chosen = proposed_calendar.or(context.default_calendar);
            new_event_calendar(calendars, chosen).map(|calendar| calendar.id)
        });
        let rrule = existing.as_ref().and_then(|card| card.rrule_text.clone());

        let calendar_options = context
            .calendars
            .iter()
            .map(|calendar| {
                SelectOption::new(calendar.display_name.clone())
                    .hue(ProjectHue::from_hex(calendar.color_hex))
            })
            .collect();
        let calendar_index = context
            .calendars
            .iter()
            .position(|calendar| Some(calendar.id) == calendar_id)
            .unwrap_or(0);
        let calendar = cx.new(|cx| {
            Select::new(
                "event-calendar",
                "Calendar",
                calendar_options,
                calendar_index,
                cx,
            )
        });
        let repeat = cx.new(|cx| Select::new("event-repeat", "Repeat", Vec::new(), 0, cx));
        let reminder_options = ReminderChoice::ALL
            .map(|choice| SelectOption::new(choice.label(&context.default_reminder)))
            .to_vec();
        let reminder_index = ReminderChoice::ALL
            .iter()
            .position(|choice| *choice == context.reminder)
            .unwrap_or(0);
        let reminder = cx.new(|cx| {
            Select::new(
                "event-reminder",
                "Reminder",
                reminder_options,
                reminder_index,
                cx,
            )
        });
        subscriptions.push(cx.subscribe_in(&calendar, window, Self::on_calendar_picked));
        subscriptions.push(cx.subscribe_in(&repeat, window, Self::on_repeat_picked));
        subscriptions.push(cx.subscribe_in(&reminder, window, |_, _, _, _, cx| cx.notify()));

        let mut editor = Self {
            root_focus: cx.focus_handle(),
            all_day_focus: cx.focus_handle(),
            question_focus: cx.focus_handle(),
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
            calendar,
            repeat,
            reminder,
            opened_with: None,
            asked_from: None,
            last_start: None,
            popover: None,
            closed_by_press: None,
            has_tried_to_save: false,
            error: None,
            _subscriptions: subscriptions,
        };
        editor.last_start = editor.typed_start(cx);
        editor.refresh_repeat_options(cx);
        editor.opened_with = Some(editor.content(cx));
        editor
    }

    pub fn existing(&self) -> Option<&CalendarEventCardVm> {
        self.existing.as_ref()
    }

    fn content(&self, cx: &App) -> FormContent {
        let text = |input: &Entity<TextInput>| input.read(cx).text().to_string();
        FormContent {
            texts: [
                text(&self.title),
                text(&self.start_date),
                text(&self.start_time),
                text(&self.end_date),
                text(&self.end_time),
                text(&self.location),
                self.notes.read(cx).text().to_string(),
            ],
            guests: self.guests.read(cx).recipients(cx),
            is_all_day: self.all_day,
            rrule: self.rrule.clone(),
            calendar_id: self.calendar_id,
            reminder: self.reminder_choice(cx),
        }
    }

    fn reminder_choice(&self, cx: &App) -> ReminderChoice {
        ReminderChoice::ALL[self.reminder.read(cx).selected()]
    }

    pub fn has_changes(&self, cx: &App) -> bool {
        self.opened_with.as_ref() != Some(&self.content(cx))
    }

    pub fn is_asking_to_discard(&self) -> bool {
        self.asked_from.is_some()
    }

    /// Escape, Cancel and the close button of the window all end up here. An open list closes
    /// first, and typed changes are not dropped without a question.
    pub fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_popover(cx) {
            return;
        }
        if self.is_asking_to_discard() {
            self.keep_editing(window, cx);
        } else if self.has_changes(cx) {
            self.asked_from = Some(
                window
                    .focused(cx)
                    .unwrap_or_else(|| self.title.focus_handle(cx)),
            );
            self.question_focus.focus(window, cx);
            cx.notify();
        } else {
            cx.emit(EventEditorEvent::Dismissed);
        }
    }

    /// A click next to the editor. Unlike Escape it closes an open list and the editor in one go,
    /// and it does not take back a question that is already asked.
    pub(crate) fn close_from_outside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popover(cx);
        if !self.is_asking_to_discard() {
            self.request_close(window, cx);
        }
    }

    fn keep_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(field) = self.asked_from.take() {
            field.focus(window, cx);
            cx.notify();
        }
    }

    /// Shows the answer the user just gave, in the invitation that is open.
    pub fn show_answer(&mut self, answer: RsvpStatus, cx: &mut Context<Self>) {
        if let Some(card) = &mut self.existing {
            note_own_answer(card, answer);
            cx.notify();
        }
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
    /// fixed and edits only change this copy. Google names a shared calendar itself as the
    /// organizer of its events, and whoever can write to that calendar can invite guests.
    fn foreign_organizer(&self) -> Option<&EmailAddress> {
        let card = self.existing.as_ref()?;
        let organizer = card.organizer.as_ref()?;
        let address = normalize_calendar_address(&organizer.email);
        let is_organizer = |owner: &str| normalize_calendar_address(owner) == address;
        let is_mine = card
            .attendees
            .iter()
            .any(|attendee| attendee.is_self && attendee.is_organizer)
            || self.context.accounts.iter().any(|account| {
                account.id == card.account_id && is_organizer(&account.primary_email)
            })
            || self.context.calendars.iter().any(|calendar| {
                calendar.id == card.calendar_id
                    && calendar.is_writable
                    && is_organizer(&calendar.remote_id_or_href)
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
        stops.extend([
            self.all_day_focus.clone(),
            self.repeat.focus_handle(cx),
            self.reminder.focus_handle(cx),
        ]);
        if !self.has_fixed_calendar() {
            stops.push(self.calendar.focus_handle(cx));
        }
        if self.foreign_organizer().is_none() {
            stops.push(self.guests.focus_handle(cx));
        }
        stops.extend([self.location.focus_handle(cx), self.notes.focus_handle(cx)]);
        stops
    }

    /// Moving an event with guests to another calendar would cancel it for them.
    fn has_fixed_calendar(&self) -> bool {
        self.existing
            .as_ref()
            .is_some_and(|card| !card.attendees.is_empty())
    }

    fn focus_neighbor(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_asking_to_discard() {
            return;
        }
        self.close_popover(cx);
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
            TextInputEvent::Cancelled => self.request_close(window, cx),
            TextInputEvent::Submitted(_) => self.confirm(window, cx),
            TextInputEvent::TabPressed => self.focus_neighbor(1, window, cx),
            TextInputEvent::BackTabPressed => self.focus_neighbor(-1, window, cx),
            TextInputEvent::Changed(_) => {
                self.error = None;
                if *input == self.start_date || *input == self.start_time {
                    self.carry_end_along(window, cx);
                    self.refresh_repeat_options(cx);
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
            RecipientFieldEvent::Cancelled => self.request_close(window, cx),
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
            MultilineInputEvent::Cancelled => self.request_close(window, cx),
            MultilineInputEvent::TabPressed => self.focus_neighbor(1, window, cx),
            MultilineInputEvent::BackTabPressed => self.focus_neighbor(-1, window, cx),
            MultilineInputEvent::PastedFiles(_)
            | MultilineInputEvent::Submitted
            | MultilineInputEvent::SelectionChanged => {}
        }
    }

    fn selects(&self) -> [&Entity<Select>; 3] {
        [&self.calendar, &self.repeat, &self.reminder]
    }

    /// Returns whether a list or a picker was open.
    pub fn close_popover(&mut self, cx: &mut Context<Self>) -> bool {
        let mut was_open = self.popover.take().is_some();
        for select in self.selects().map(Entity::clone) {
            was_open |= select.update(cx, |select, cx| select.close(cx));
        }
        cx.notify();
        was_open
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_asking_to_discard() {
            cx.emit(EventEditorEvent::Dismissed);
            return;
        }
        match &self.popover {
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
            problems.push((EditorField::Guests, "A guest address is incomplete"));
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
        self.keep_editing(window, cx);
        self.close_popover(cx);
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
        let reminder = self.reminder_choice(cx);
        cx.emit(if is_unchanged && reminder == self.context.reminder {
            EventEditorEvent::Dismissed
        } else {
            EventEditorEvent::Save {
                request: (!is_unchanged).then(|| Box::new(request)),
                reminder,
            }
        });
    }

    pub fn show_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(message.into());
        cx.notify();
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
        let Some(popover) = &mut self.popover else {
            return;
        };
        let count = match popover.kind {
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

    fn refresh_repeat_options(&mut self, cx: &mut Context<Self>) {
        let start = self.repeat_start(cx);
        let choices = self.repeat_choices(cx);
        let selected = choices
            .iter()
            .position(|choice| *choice == self.rrule)
            .unwrap_or(0);
        let options = choices
            .iter()
            .map(|choice| {
                SelectOption::new(repeat_label(choice.as_deref(), start, self.context.tz))
            })
            .collect();
        self.repeat
            .update(cx, |repeat, cx| repeat.set_options(options, selected, cx));
    }

    fn on_repeat_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = event;
        let Some(rrule) = self.repeat_choices(cx).into_iter().nth(*index) else {
            return;
        };
        let start = self.repeat_start(cx);
        let starts_too_late =
            rrule.as_deref() == RepeatPreset::Weekdays.rrule() && is_weekend(start);
        self.rrule = rrule;
        self.error = None;
        if starts_too_late {
            let days_to_monday = 7 - i64::from(start.weekday().num_days_from_monday());
            let monday = format_iso_date(start + Duration::days(days_to_monday));
            self.start_date
                .update(cx, |input, cx| input.set_text(monday, window, cx));
        }
        cx.notify();
    }

    fn on_calendar_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = event;
        self.calendar_id = self
            .context
            .calendars
            .get(*index)
            .map(|calendar| calendar.id);
        self.error = None;
        cx.notify();
    }

    fn toggle_all_day(&mut self, cx: &mut Context<Self>) {
        self.all_day = !self.all_day;
        self.popover = None;
        self.error = None;
        self.last_start = self.typed_start(cx);
        cx.notify();
    }

    fn render_problem(label: &'static str, problem: &'static str, cx: &App) -> gpui::Div {
        let color = cx.noon().colors.danger.text;
        div()
            .debug_selector(move || format!("event-problem-{label}"))
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(px(TypeScale::XS))
            .text_color(color)
            .child(Icon::new(IconName::AlertCircle).size(12.0).color(color))
            .child(problem)
    }

    fn render_row(
        &self,
        label: &'static str,
        control: impl IntoElement,
        problems: impl IntoIterator<Item = (&'static str, Option<&'static str>)>,
        cx: &App,
    ) -> gpui::Div {
        let problems = problems
            .into_iter()
            .filter_map(|(field, problem)| Some(Self::render_problem(field, problem?, cx)));
        div()
            .flex()
            .items_start()
            .gap(px(LABEL_GAP))
            .child(
                div()
                    .w(px(LABEL_WIDTH))
                    .h(px(ControlHeight::SM))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .text_size(px(TypeScale::SM))
                    .text_color(cx.noon().colors.text_2)
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h(px(ControlHeight::SM))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(6.0))
                    .child(control)
                    .children(problems),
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
            .first_weekday(self.context.week_start.weekday().num_days_from_sunday())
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

    fn render_all_day_switch(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tokens = cx.noon();
        let focus_bg = tokens.colors.surface;
        let focus_ring = tokens.shadows.focus_ring;
        div()
            .id("event-all-day-toggle")
            .debug_selector(|| "event-all-day-switch".to_string())
            .track_focus(&self.all_day_focus)
            .flex()
            .items_center()
            .gap(px(8.0))
            .rounded(px(Radius::FULL))
            .text_size(px(TypeScale::SM))
            .text_color(tokens.colors.text_1)
            .cursor_pointer()
            .focus_visible(move |style| style.bg(focus_bg).shadow(focus_ring))
            // A click leaves the caret in the field the user is typing in.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_all_day(cx)))
            .child("All day")
            .child(Switch::new("event-all-day").checked(self.all_day))
    }

    /// The days and the length in words, which the typed dates do not show.
    fn describe_span(&self, cx: &App) -> Option<String> {
        let (start, end) = (self.typed_start(cx)?, self.typed_end(cx)?);
        let (from, until) = self.typed_span(cx).filter(|(from, until)| until > from)?;
        let length = until - from;
        let length = match (self.all_day, length.num_days()) {
            (true, 1) => "1 day".to_string(),
            (true, days) => format!("{days} days"),
            (false, _) => format_duration_en(length.num_minutes()),
        };
        let day = |date: NaiveDate| date.format("%A").to_string();
        Some(if start.date() == end.date() {
            format!("{}, {length}", day(start.date()))
        } else {
            format!("{} to {}, {length}", day(start.date()), day(end.date()))
        })
    }

    fn render_starts(&self, cx: &mut Context<Self>) -> gpui::Div {
        let date = self.render_picker_field(
            EditorPopover::StartDate,
            &self.start_date,
            DATE_FIELD_WIDTH,
            cx,
        );
        let time = (!self.all_day).then(|| {
            self.render_picker_field(
                EditorPopover::StartTime,
                &self.start_time,
                TIME_FIELD_WIDTH,
                cx,
            )
        });
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(date)
            .children(time)
            .child(div().flex_1())
            .child(self.render_all_day_switch(cx))
    }

    fn render_ends(&self, cx: &mut Context<Self>) -> gpui::Div {
        let date =
            self.render_picker_field(EditorPopover::EndDate, &self.end_date, DATE_FIELD_WIDTH, cx);
        let time = (!self.all_day).then(|| {
            self.render_picker_field(EditorPopover::EndTime, &self.end_time, TIME_FIELD_WIDTH, cx)
        });
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(date)
            .children(time)
            .child(
                div()
                    .debug_selector(|| "event-length".to_string())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .pl(px(6.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(cx.noon().colors.text_2)
                    .font_features(tabular_nums())
                    .children(self.describe_span(cx)),
            )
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
            .bg(colors.field)
            .px(px(10.0))
            .py(px(5.0))
            .child(content)
    }

    fn render_guests(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        if self.foreign_organizer().is_some() {
            let attendees = self.existing.iter().flat_map(|card| &card.attendees);
            return render_guest_rows(&attendees.cloned().collect::<Vec<_>>(), cx);
        }
        let is_focused = self.guests.focus_handle(cx).is_focused(window);
        let guests = self.guests.read(cx).recipients(cx);
        let hint = "Guests get an invitation when you save.";
        let replies = self.describe_replies(&guests);
        let shows_placeholder = guests.is_empty() && !is_focused;
        let field = div()
            .relative()
            .child(self.guests.clone())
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
            .gap(px(6.0))
            .child(
                self.render_boxed(is_focused, field, cx)
                    .debug_selector(|| "event-guests-field".to_string())
                    .py(px(2.0)),
            )
            .when(!guests.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(match replies {
                            Some(replies) => format!("{replies}. {hint}"),
                            None => hint.to_string(),
                        }),
                )
            })
    }

    /// "2 accepted, 1 maybe" for the guests that are still on the list.
    fn describe_replies(&self, guests: &[EmailAddress]) -> Option<String> {
        let card = self.existing.as_ref()?;
        let count = |status: RsvpStatus| {
            let attendees = card.attendees.iter();
            attendees
                .filter(|attendee| attendee.partstat == status && !attendee.is_organizer)
                .filter(|attendee| {
                    let mut guests = guests.iter();
                    guests.any(|guest| guest.email.eq_ignore_ascii_case(attendee.email.trim()))
                })
                .count()
        };
        let counts: Vec<String> = [
            (RsvpStatus::Accepted, "accepted"),
            (RsvpStatus::Tentative, "maybe"),
            (RsvpStatus::Declined, "declined"),
            (RsvpStatus::NeedsAction, "without a reply"),
        ]
        .into_iter()
        .map(|(status, label)| (count(status), label))
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect();
        (!counts.is_empty()).then(|| counts.join(", "))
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
                    Button::outline("event-join", "Join Meeting")
                        .size(ButtonSize::Xs)
                        .leading_icon(IconName::External)
                        .on_click(move |_, _, cx| open_external_web_url(&url, cx)),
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

    fn render_calendar(&self) -> AnyElement {
        let fixed = self.existing.as_ref().filter(|_| self.has_fixed_calendar());
        let Some(card) = fixed else {
            return self.calendar.clone().into_any_element();
        };
        div()
            .h(px(ControlHeight::SM))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(TypeScale::SM))
            .child(Dot::project(ProjectHue::from_hex(card.calendar_color_hex)).size(8.0))
            .child(div().min_w_0().truncate().child(card.calendar_name.clone()))
            .into_any_element()
    }

    fn render_form(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let problems = self.problems(cx);
        let problem = |field| self.visible_problem(field, &problems, window, cx);
        let start_problem = ("Starts", problem(EditorField::Start));
        let end_problem = ("Ends", problem(EditorField::End));
        let repeat_problem = ("Repeat", problem(EditorField::Repeat));
        let calendar_problem = ("Calendar", problem(EditorField::Calendar));
        let guests_problem = ("Guests", problem(EditorField::Guests));
        let starts = self.render_starts(cx);
        let ends = self.render_ends(cx);
        let guests = self.render_guests(window, cx);
        let meeting = self
            .conference_url(cx)
            .map(|url| self.render_meeting_link(url, cx));
        let is_writing_notes = self.notes.focus_handle(cx).is_focused(window);
        let notes = self.render_boxed(is_writing_notes, self.notes.clone(), cx);

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(self.render_row("Starts", starts, [start_problem], cx))
            .child(self.render_row("Ends", ends, [end_problem], cx))
            .child(self.render_row("Repeat", self.repeat.clone(), [repeat_problem], cx))
            .child(self.render_row("Reminder", self.reminder.clone(), [], cx))
            .child(self.render_row("Calendar", self.render_calendar(), [calendar_problem], cx))
            .child(self.render_row("Guests", guests, [guests_problem], cx))
            .child(self.render_row("Location", self.location.clone(), [], cx))
            .children(meeting.map(|meeting| self.render_row("Meeting", meeting, [], cx)))
            .child(self.render_row("Notes", notes, [], cx))
    }

    fn render_rsvp(&self, status: RsvpStatus, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let organizer = self
            .foreign_organizer()
            .map(|organizer| format!("Invitation from {}", person_label(organizer)));
        let editor = cx.entity();
        let control = RsvpControl {
            ids: ["rsvp-accept", "rsvp-maybe", "rsvp-decline"],
            status,
            is_disabled: false,
            on_answer: Rc::new(move |response, _, cx| {
                editor.update(cx, |_, cx| cx.emit(EventEditorEvent::Respond(response)))
            }),
        };
        div()
            .debug_selector(|| "event-rsvp".to_string())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(14.0))
            .py(px(12.0))
            .rounded(px(Radius::MD))
            .bg(colors.surface_2)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(rsvp_badge())
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(answer_sentence(status)),
                            )
                            .children(organizer.map(|organizer| {
                                div()
                                    .truncate()
                                    .text_size(px(TypeScale::XS))
                                    .text_color(colors.text_2)
                                    .child(organizer)
                            })),
                    ),
            )
            .child(control.render(&colors))
    }

    fn render_footer_note(&self, cx: &App) -> Option<gpui::Div> {
        let colors = cx.noon().colors;
        self.foreign_organizer()?;
        Some(
            div()
                .debug_selector(|| "event-only-own-copy".to_string())
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .child(Icon::new(IconName::Info).size(12.0).color(colors.text_3))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child("Only you will see these changes"),
                ),
        )
    }

    fn render_header(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let heading = if self.existing.is_some() {
            "Edit Event"
        } else {
            "New Event"
        };
        let problems = self.problems(cx);
        let title_problem = self.visible_problem(EditorField::Title, &problems, window, cx);
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(window_titlebar(
                "event-editor-titlebar",
                heading,
                window,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .px(px(SIDE_PADDING))
                    .pt(px(14.0))
                    .child(self.title.clone())
                    .children(
                        title_problem.map(|problem| Self::render_problem("Title", problem, cx)),
                    ),
            )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let bar = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(SIDE_PADDING))
            .py(px(12.0))
            .border_t_1()
            .border_color(colors.border);
        if self.is_asking_to_discard() {
            let question = if self.existing.is_some() {
                "Discard your changes?"
            } else {
                "Discard this event?"
            };
            return bar
                .debug_selector(|| "event-discard-question".to_string())
                .track_focus(&self.question_focus)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(TypeScale::SM))
                        .font_weight(FontWeight::MEDIUM)
                        .child(question),
                )
                .child(
                    div()
                        .debug_selector(|| "event-keep-editing".to_string())
                        .child(
                            Button::outline("event-keep-editing", "Keep Editing")
                                .size(ButtonSize::Sm)
                                .kbd("esc")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.keep_editing(window, cx)
                                })),
                        ),
                )
                .child(
                    div().debug_selector(|| "event-discard".to_string()).child(
                        Button::danger("event-discard", "Discard")
                            .size(ButtonSize::Sm)
                            .kbd("↵")
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(EventEditorEvent::Dismissed)
                            })),
                    ),
                )
                .rise_in(
                    "event-discard-question",
                    SETTLE_RISE_PX,
                    MotionDuration::SETTLE,
                )
                .into_any_element();
        }
        bar.when(self.existing.is_some(), |el| {
            el.child(
                Button::danger_ghost("event-delete", "Delete")
                    .size(ButtonSize::Sm)
                    .leading_icon(IconName::Trash)
                    .on_click(
                        cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(EventEditorEvent::Delete)),
                    ),
            )
        })
        .children(self.render_footer_note(cx))
        .child(div().flex_1())
        .child(
            div().debug_selector(|| "event-cancel".to_string()).child(
                Button::outline("event-cancel", "Cancel")
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.request_close(window, cx)
                    })),
            ),
        )
        .child(
            div().debug_selector(|| "event-save".to_string()).child(
                Button::primary("event-save", "Save")
                    .size(ButtonSize::Sm)
                    .when_some(shortcuts::hint(&SaveEvent, cx), Button::kbd)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.save(window, cx)),
                    ),
            ),
        )
        .into_any_element()
    }
}

impl Focusable for EventEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.is_asking_to_discard() {
            self.question_focus.clone()
        } else {
            self.title.focus_handle(cx)
        }
    }
}

impl Render for EventEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let fields = self.render_form(window, cx);
        let rsvp = self
            .existing
            .as_ref()
            .and_then(invited_status)
            .map(|status| self.render_rsvp(status, cx));
        let error = self.error.clone().map(|error| {
            div()
                .debug_selector(|| "event-error".to_string())
                .text_size(px(TypeScale::XS))
                .text_color(colors.danger.text)
                .child(error)
        });

        div()
            .key_context(format!("{CTX_POPOVER} {CTX_EVENT_EDITOR}").as_str())
            .track_focus(&self.root_focus)
            .debug_selector(|| "event-editor".to_string())
            .size_full()
            .flex()
            .flex_col()
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &SaveEvent, window, cx| this.save(window, cx)))
            .on_action(
                cx.listener(|this, _: &InputTab, window, cx| this.focus_neighbor(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &InputBackTab, window, cx| {
                    this.focus_neighbor(-1, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &NextControl, window, cx| this.focus_neighbor(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PrevControl, window, cx| {
                    this.focus_neighbor(-1, window, cx)
                }),
            )
            .child(self.render_header(window, cx))
            .child(
                div()
                    .id("event-editor-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(SIDE_PADDING))
                    .pt(px(14.0))
                    .pb(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .children(rsvp)
                    .child(fields)
                    .children(error),
            )
            .child(self.render_footer(cx))
    }
}

/// The calendar a new event goes to: the one the user chose, else the primary one.
pub(crate) fn new_event_calendar(
    calendars: &[Calendar],
    chosen: Option<CalendarId>,
) -> Option<&Calendar> {
    let writable = || calendars.iter().filter(|calendar| calendar.is_writable);
    writable()
        .find(|calendar| Some(calendar.id) == chosen)
        .or_else(|| writable().find(|calendar| calendar.is_primary))
        .or_else(|| writable().next())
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
