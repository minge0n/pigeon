use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use gpui::{
    AnyElement, App, Context, EventEmitter, Render, SharedString, Window, div, prelude::*, px,
    relative,
};
use noon::utils::dates::format_duration_en;
use noon::{
    Avatar, AvatarSize, Badge, BadgeTone, Button, ButtonSize, ControlHeight, FontWeight, Icon,
    IconName, NoonAppExt, ProjectHue, Radius, TypeScale, tabular_nums,
};
use pigeon_core::model::{EventAttendee, EventId, RecurrenceScope, RsvpStatus};

use crate::account_identity::{person_label, visible_name, visible_text};
use crate::bridge::{BackendError, CalendarEventCardVm, CalendarRsvpAction, MailUiBackend};
use crate::calendar_layout::format_event_span;
use crate::calendar_menu::invited_status;
use crate::calendar_recurrence::summarize_rrule;
use crate::calendar_series::calendar_error_message;
use crate::external_urls::open_external_web_url;
use crate::rsvp::{RsvpControl, answer_badge, answer_sentence, rsvp_badge};

/// How far from its old time an event that was moved is looked for.
const MOVED_EVENT_SEARCH: Duration = Duration::days(14);
const ICON_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 20.0;

/// The occurrence of an event that started at `start_utc`, or the closest one when it was moved.
pub(crate) fn find_occurrence(
    backend: &dyn MailUiBackend,
    event_id: EventId,
    start_utc: DateTime<Utc>,
) -> Option<CalendarEventCardVm> {
    let window = (
        start_utc - MOVED_EVENT_SEARCH,
        start_utc + MOVED_EVENT_SEARCH,
    );
    backend
        .list_calendar_occurrences(window.0, window.1, false)
        .into_iter()
        .filter(|event| event.event_id == event_id)
        .min_by_key(|event| (event.start_utc - start_utc).abs())
}

/// Sends the user's answer to an invitation on the calendar.
pub(crate) fn answer_event(
    backend: &dyn MailUiBackend,
    event: &CalendarEventCardVm,
    response: RsvpStatus,
) -> Result<RsvpStatus, BackendError> {
    backend.respond_calendar_rsvp(CalendarRsvpAction {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        event_id: event.event_id,
        ical_uid: event.ical_uid.clone(),
        sequence: event.sequence,
        scope: RecurrenceScope::EntireSeries,
        response,
        source_message_id: None,
    })
}

/// Shows the answer the user just gave, before the calendar is read again.
pub(crate) fn note_own_answer(event: &mut CalendarEventCardVm, answer: RsvpStatus) {
    event.self_rsvp = Some(answer);
    for attendee in event.attendees.iter_mut().filter(|guest| guest.is_self) {
        attendee.partstat = answer;
    }
}

/// The organizer and the guests, each with an answer.
pub(crate) fn render_guest_rows(attendees: &[EventAttendee], cx: &App) -> gpui::Div {
    let colors = cx.noon().colors;
    let (organizers, guests): (Vec<_>, Vec<_>) =
        attendees.iter().partition(|attendee| attendee.is_organizer);
    let rows = organizers.into_iter().chain(guests).map(|attendee| {
        let name = visible_name(attendee.display_name.as_deref())
            .unwrap_or_else(|| visible_text(&attendee.email));
        let badge = if attendee.is_organizer {
            Badge::new("Organizer").tone(BadgeTone::Outline)
        } else {
            answer_badge(attendee.partstat)
        };
        div()
            .min_h(px(ControlHeight::SM))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(TypeScale::SM))
            .child(Avatar::new(name.clone()).size(AvatarSize::Sm))
            .child(div().min_w_0().truncate().child(name))
            .when(attendee.is_self, |el| {
                el.child(div().text_color(colors.text_3).child("(you)"))
            })
            .child(div().flex_1())
            .child(badge)
    });
    div().flex().flex_col().gap(px(2.0)).children(rows)
}

pub(crate) enum EventDetailsEvent {
    Answered(RsvpStatus),
}

/// Everything about one event, to read and to answer. The popover of the calendar and the viewer
/// window both show it.
pub struct EventDetails {
    backend: Arc<dyn MailUiBackend>,
    event: CalendarEventCardVm,
    is_gone: bool,
    error: Option<SharedString>,
}

impl EventEmitter<EventDetailsEvent> for EventDetails {}

impl EventDetails {
    pub(crate) fn new(backend: Arc<dyn MailUiBackend>, event: CalendarEventCardVm) -> Self {
        Self {
            backend,
            event,
            is_gone: false,
            error: None,
        }
    }

    pub fn event(&self) -> &CalendarEventCardVm {
        &self.event
    }

    /// Whether the event was deleted after this opened.
    pub fn is_gone(&self) -> bool {
        self.is_gone
    }

    /// Reads the event again. One that was moved is followed to its new time.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let found = find_occurrence(
            self.backend.as_ref(),
            self.event.event_id,
            self.event.start_utc,
        );
        self.is_gone = found.is_none();
        if let Some(event) = found {
            self.event = event;
        }
        cx.notify();
    }

    fn answer(&mut self, response: RsvpStatus, cx: &mut Context<Self>) {
        match answer_event(self.backend.as_ref(), &self.event, response) {
            Ok(status) => {
                self.error = None;
                note_own_answer(&mut self.event, status);
                cx.emit(EventDetailsEvent::Answered(status));
            }
            Err(err) => self.error = Some(calendar_error_message(err).into()),
        }
        cx.notify();
    }

    fn render_line(
        &self,
        selector: &'static str,
        icon: IconName,
        content: impl IntoElement,
        cx: &App,
    ) -> gpui::Div {
        div()
            .debug_selector(move || selector.to_string())
            .flex()
            .items_start()
            .gap(px(10.0))
            .min_w_0()
            .child(
                div()
                    .flex_shrink_0()
                    .h(px(LINE_HEIGHT))
                    .flex()
                    .items_center()
                    .child(
                        Icon::new(icon)
                            .size(ICON_SIZE)
                            .color(cx.noon().colors.text_3),
                    ),
            )
            .child(div().flex_1().min_w_0().child(content))
    }

    fn render_when(&self, cx: &App) -> gpui::Div {
        let event = &self.event;
        let tz = self.backend.display_timezone();
        let when = format_event_span(event.start_utc, event.end_utc, event.is_all_day, tz);
        let length = (!event.is_all_day).then(|| {
            let minutes = (event.end_utc - event.start_utc).num_minutes();
            format!(" · {}", format_duration_en(minutes))
        });
        let repeats = event
            .rrule_text
            .as_deref()
            .map(|rule| summarize_rrule(rule, tz));
        let content = div()
            .font_features(tabular_nums())
            .child(format!("{when}{}", length.unwrap_or_default()))
            .children(
                repeats.map(|repeats| div().text_color(cx.noon().colors.text_2).child(repeats)),
            );
        self.render_line("event-when", IconName::Clock, content, cx)
    }

    fn render_meeting(&self, url: String, cx: &App) -> gpui::Div {
        let shown = url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string();
        let label = meeting_service(&url).map_or("Join Meeting".to_string(), |service| {
            format!("Join {service}")
        });
        let content = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .flex_shrink_0()
                    .debug_selector(|| "event-details-join".to_string())
                    .child(
                        Button::primary("event-details-join", label)
                            .size(ButtonSize::Xs)
                            .trailing_icon(IconName::ArrowUpRight)
                            .on_click(move |_, _, cx| open_external_web_url(&url, cx)),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(cx.noon().colors.text_3)
                    .child(shown),
            );
        self.render_line("event-meeting", IconName::Link, content, cx)
    }

    fn render_rsvp(&self, status: RsvpStatus, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let details = cx.entity();
        let control = RsvpControl {
            ids: ["details-accept", "details-maybe", "details-decline"],
            status,
            is_disabled: self.is_gone,
            on_answer: Rc::new(move |response, _, cx| {
                details.update(cx, |details, cx| details.answer(response, cx))
            }),
        };
        div()
            .debug_selector(|| "event-details-rsvp".to_string())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(12.0))
            .rounded(px(Radius::MD))
            .bg(colors.surface_2)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .child(rsvp_badge())
                    .child(answer_sentence(status)),
            )
            .child(control.render(&colors))
            .into_any_element()
    }

    fn describe_guests(&self) -> Option<String> {
        let event = &self.event;
        let organizer = event.organizer.as_ref();
        let organizer = organizer.map(person_label);
        let guests = event.attendees.iter();
        let count = guests.filter(|attendee| !attendee.is_organizer).count();
        let guests = match count {
            0 => None,
            1 => Some("1 guest".to_string()),
            count => Some(format!("{count} guests")),
        };
        match (organizer, guests) {
            (Some(organizer), Some(guests)) => Some(format!("{organizer} · {guests}")),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        }
    }
}

/// The name of the service behind a meeting link, when it is one that people know.
fn meeting_service(url: &str) -> Option<&'static str> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let is_at = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    if is_at("meet.google.com") {
        Some("Google Meet")
    } else if is_at("teams.microsoft.com") || is_at("teams.live.com") {
        Some("Teams")
    } else if is_at("zoom.us") {
        Some("Zoom")
    } else {
        None
    }
}

impl Render for EventDetails {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let event = &self.event;
        let hue = ProjectHue::from_hex(event.calendar_color_hex);
        let is_declined = event.self_rsvp == Some(RsvpStatus::Declined);
        let summary = if event.summary.trim().is_empty() {
            "(no title)".to_string()
        } else {
            event.summary.clone()
        };
        let location = event
            .location
            .clone()
            .filter(|location| event.conference_url.as_ref() != Some(location));
        let notes = Some(event.description.trim().to_string()).filter(|notes| !notes.is_empty());
        let rsvp = invited_status(event).map(|status| self.render_rsvp(status, cx));
        let guests = self.describe_guests().map(|headline| {
            let rows = render_guest_rows(&self.event.attendees, cx);
            let content = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(headline)
                .when(!self.event.attendees.is_empty(), |el| el.child(rows));
            self.render_line("event-guests", IconName::Users, content, cx)
        });
        let meeting = self.event.conference_url.clone();

        div()
            .debug_selector(|| "event-details".to_string())
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .text_size(px(TypeScale::SM))
            .line_height(px(LINE_HEIGHT))
            .text_color(colors.text_1)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(TypeScale::XL))
                            .line_height(relative(1.3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(is_declined, |el| el.line_through())
                            .child(summary),
                    )
                    .child(
                        div()
                            .debug_selector(|| "event-calendar-pill".to_string())
                            .child(Badge::project(self.event.calendar_name.clone(), hue)),
                    ),
            )
            .when(self.is_gone, |el| {
                el.child(
                    div()
                        .debug_selector(|| "event-gone".to_string())
                        .text_color(colors.danger.text)
                        .child("This event was deleted"),
                )
            })
            .children(rsvp)
            .child(self.render_when(cx))
            .children(meeting.map(|url| self.render_meeting(url, cx)))
            .children(location.map(|location| {
                self.render_line("event-location", IconName::Building, location, cx)
            }))
            .children(guests)
            .children(
                notes.map(|notes| self.render_line("event-notes", IconName::FileText, notes, cx)),
            )
            .children(self.error.clone().map(|error| {
                div()
                    .debug_selector(|| "event-details-error".to_string())
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.danger.text)
                    .child(error)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meeting_link_names_a_service_only_by_its_own_host() {
        for (url, service) in [
            ("https://meet.google.com/abc-defg-hij", Some("Google Meet")),
            ("https://teams.microsoft.com/l/meetup-join/1", Some("Teams")),
            ("https://us02web.zoom.us/j/123", Some("Zoom")),
            ("https://notzoom.us/j/123", None),
            ("https://acme.dev/?next=meet.google.com", None),
        ] {
            assert_eq!(meeting_service(url), service, "{url}");
        }
    }
}
