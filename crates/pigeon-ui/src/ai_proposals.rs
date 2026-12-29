use chrono::{DateTime, Duration, Utc};
use gpui::{App, SharedString};
use pigeon_ai::{PendingChatAction, TriageAction};
use pigeon_core::ical::Tz;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{
    AccountId, CalendarId, CollectionId, EmailAddress, MessageId, ThreadId, ThreadSummary,
};

use crate::account_identity::{visible_name, visible_text};
use crate::bridge::{ComposerDraftPayload, MailUiBackend};
use crate::calendar::default_event_minutes;
use crate::calendar_layout::format_event_span;
use crate::composer::answered_message;
use crate::composer_draft::{blank_draft, default_sender, response_draft};
use crate::event_prefill::{EventPrefill, EventTime, guests_from};
use crate::folder_picker::takes_mail;
use crate::folder_tree::folder_name;
use crate::local_time::local_time;
use crate::preferences::Preferences;
use crate::recipient_field::parse_recipient;
use crate::thread_list_triage::conversations;

/// Something the assistant suggests to do, checked against the mailbox. It happens only when the
/// user says so on its card.
#[derive(Debug, Clone)]
pub(crate) enum Proposal {
    Message {
        draft: Box<ComposerDraftPayload>,
        /// The message without the signature below it.
        text: String,
    },
    Event {
        event: Box<EventPrefill>,
        when: String,
        calendar: Option<ProposedCalendar>,
    },
    Triage {
        title: String,
        threads: Vec<ThreadSummary>,
        change: TriageChange,
    },
    /// Why Pigeon cannot do what was suggested.
    Unusable(SharedString),
}

/// The calendar that a proposed event goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProposedCalendar {
    pub(crate) name: String,
    pub(crate) color_hex: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TriageChange {
    Done,
    Snooze(DateTime<Utc>),
    Star(bool),
    Pin(bool),
    Move {
        account_id: AccountId,
        folder_id: CollectionId,
        folder_name: String,
    },
}

impl TriageChange {
    /// What the card says it will do.
    fn title(&self, count: usize, tz: Tz) -> String {
        let count = conversations(count);
        match self {
            Self::Done => format!("Mark {count} as done"),
            Self::Snooze(until) => {
                let until = local_time(*until, tz).format("%a, %b %-d, %H:%M");
                format!("Snooze {count} until {until}")
            }
            Self::Star(true) => format!("Star {count}"),
            Self::Star(false) => format!("Unstar {count}"),
            Self::Pin(true) => format!("Pin {count}"),
            Self::Pin(false) => format!("Unpin {count}"),
            Self::Move { folder_name, .. } => format!("Move {count} to {folder_name}"),
        }
    }

    /// Whether the conversation is not already the way this would leave it.
    pub(crate) fn changes(&self, thread: &ThreadSummary) -> bool {
        match self {
            Self::Done => !thread.is_done_archived,
            Self::Star(is_on) => thread.is_starred != *is_on,
            Self::Pin(is_on) => thread.is_pinned != *is_on,
            Self::Snooze(_) | Self::Move { .. } => true,
        }
    }
}

fn recipients(addresses: &[String]) -> Vec<EmailAddress> {
    let shown = shown_people(addresses);
    shown
        .iter()
        .filter_map(|address| parse_recipient(address))
        .collect()
}

/// People as the card shows them, so that nobody else gets the message or the invitation.
fn shown_people(addresses: &[String]) -> Vec<String> {
    addresses
        .iter()
        .map(|address| visible_text(address))
        .collect()
}

impl Proposal {
    pub(crate) fn of(action: PendingChatAction, backend: &dyn MailUiBackend, cx: &App) -> Self {
        let checked = match action {
            PendingChatAction::OpenComposeDraft {
                account_id,
                to,
                cc,
                subject,
                body_text,
            } => new_message(account_id, &to, &cc, subject, &body_text, backend, cx),
            PendingChatAction::OpenReplyDraft {
                thread_id,
                message_id,
                reply_all,
                body_text,
            } => reply(&thread_id, message_id, reply_all, &body_text, backend, cx),
            PendingChatAction::ProposeCalendarEvent {
                calendar_id,
                title,
                start_iso,
                end_iso,
                all_day,
                location,
                guests,
                notes,
            } => {
                let tz = backend.display_timezone();
                let length = Duration::minutes(default_event_minutes(cx));
                EventTime::parse(&start_iso, Some(&end_iso), all_day, length, tz)
                    .map(|time| {
                        let event = EventPrefill {
                            title: visible_text(&title),
                            start: time.start,
                            end: time.end,
                            is_all_day: time.is_all_day,
                            location: visible_name(location.as_deref()),
                            notes: notes.unwrap_or_default(),
                            guests: guests_from(&shown_people(&guests)),
                            calendar_id: calendar_id.and_then(|id| id.parse::<CalendarId>().ok()),
                        };
                        let default = Preferences::global(cx).default_calendar;
                        let calendars = backend.calendars();
                        let calendar = event.calendar(&calendars, default);
                        Self::Event {
                            when: format_event_span(time.start, time.end, time.is_all_day, tz),
                            calendar: calendar.map(|calendar| ProposedCalendar {
                                name: calendar.display_name.clone(),
                                color_hex: calendar.color_hex,
                            }),
                            event: Box::new(event),
                        }
                    })
                    .ok_or("This event has no time that Pigeon can read.")
            }
            PendingChatAction::ConfirmThreadTriage { thread_ids, action } => {
                triage(&thread_ids, action, backend)
            }
        };
        checked.unwrap_or_else(|reason| Self::Unusable(reason.into()))
    }
}

/// Puts the text above the signature that `blank` has.
fn message(blank: ComposerDraftPayload, text: &str) -> Proposal {
    let text = text.trim().to_string();
    Proposal::Message {
        draft: Box::new(ComposerDraftPayload {
            markdown_body: format!("{text}{}", blank.markdown_body),
            ..blank
        }),
        text,
    }
}

fn new_message(
    account_id: Option<String>,
    to: &[String],
    cc: &[String],
    subject: String,
    body: &str,
    backend: &dyn MailUiBackend,
    cx: &App,
) -> Result<Proposal, &'static str> {
    let accounts = backend.mail_accounts();
    let chosen: Option<AccountId> = account_id.and_then(|id| id.parse().ok());
    let sender = accounts
        .iter()
        .find(|account| Some(account.id) == chosen)
        .or_else(|| default_sender(&accounts, cx))
        .ok_or("Connect a mail account in Settings to write messages.")?;
    let draft = ComposerDraftPayload {
        to: recipients(to),
        cc: recipients(cc),
        subject: visible_text(&subject),
        ..blank_draft(sender, ComposeMode::New, cx)
    };
    Ok(message(draft, body))
}

fn reply(
    thread_id: &str,
    message_id: Option<String>,
    reply_all: bool,
    body: &str,
    backend: &dyn MailUiBackend,
    cx: &App,
) -> Result<Proposal, &'static str> {
    const GONE: &str = "The conversation that this answers is no longer here.";
    let thread_id: ThreadId = thread_id.parse().map_err(|_| GONE)?;
    let thread = backend.load_thread_detail(thread_id).ok_or(GONE)?;
    let message_id: Option<MessageId> = message_id.and_then(|id| id.parse().ok());
    let mode = match reply_all {
        true => ComposeMode::ReplyAll,
        false => ComposeMode::Reply,
    };
    let parent = answered_message(&thread, message_id);
    let draft = response_draft(&backend.mail_accounts(), mode, &thread, parent, cx)
        .ok_or("Connect a mail account in Settings to write messages.")?;
    Ok(message(draft, body))
}

fn triage(
    thread_ids: &[String],
    action: TriageAction,
    backend: &dyn MailUiBackend,
) -> Result<Proposal, &'static str> {
    let mut threads: Vec<ThreadSummary> = Vec::new();
    for id in thread_ids {
        let thread = id.parse().ok().and_then(|id| backend.thread_summary(id));
        threads.extend(thread.filter(|it| threads.iter().all(|known| known.id != it.id)));
    }
    if threads.is_empty() {
        return Err("These conversations are no longer here.");
    }
    let change = match action {
        TriageAction::ArchiveDone => TriageChange::Done,
        TriageAction::Star => TriageChange::Star(true),
        TriageAction::Unstar => TriageChange::Star(false),
        TriageAction::Pin => TriageChange::Pin(true),
        TriageAction::Unpin => TriageChange::Pin(false),
        TriageAction::SnoozeUntil { until_iso } => {
            let tz = backend.display_timezone();
            let time = EventTime::parse(&until_iso, None, false, Duration::zero(), tz)
                .ok_or("This snooze has no time that Pigeon can read.")?;
            if time.start <= Utc::now() {
                return Err("The time to snooze until has already passed.");
            }
            TriageChange::Snooze(time.start)
        }
        TriageAction::MoveToFolder { folder_id } => {
            let folder_id: Option<CollectionId> = folder_id.parse().ok();
            let folder = backend
                .collections(None)
                .into_iter()
                .find(|folder| Some(folder.id) == folder_id && takes_mail(folder.system_role))
                .ok_or("There is no such folder to move mail to.")?;
            let stays_in_account = threads
                .iter()
                .all(|thread| thread.account_id == folder.account_id);
            if !stays_in_account {
                return Err("Mail can't move to a folder of another account.");
            }
            TriageChange::Move {
                account_id: folder.account_id,
                folder_id: folder.id,
                folder_name: folder_name(&folder).to_string(),
            }
        }
    };
    threads.retain(|thread| change.changes(thread));
    if threads.is_empty() {
        return Err("These conversations are already the way this would leave them.");
    }
    Ok(Proposal::Triage {
        title: change.title(threads.len(), backend.display_timezone()),
        threads,
        change,
    })
}
